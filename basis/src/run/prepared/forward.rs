//! The task that carries a turn's events to the sink while the turn runs.
//!
//! Split out of [`prepared`](super) because it is a different job from driving
//! a turn: this runs concurrently with one, on its own task, and it is the only
//! place in basis where the approver is called and where a session event becomes
//! a basis [`Event`]. It also has the run's least obvious rule in it — the
//! forwarder must outlive a failed sink — and that rule is easier to keep true
//! when the code it governs is by itself.

use mentra::{
    SessionEvent, SessionEventReceiver, SessionPermissionHandle,
    error::RuntimeError,
    session::{PermissionDecision, PermissionRuleScope},
};
use tokio::sync::{
    broadcast::error::{RecvError, TryRecvError},
    oneshot,
};

use crate::{
    approval::{ApprovalAnswer, ApprovalDecision, ApprovalRequest, Approver},
    event::{Event, NoticeSeverity},
    run::{EventDelivery, EventSink, EventWriteFailure},
};

/// One writer owns failure state from the first forwarded event through
/// RunFinished. Muting it leaves the approval path intact.
pub(super) struct Forwarded<S> {
    pub(super) sink: S,
    pub(super) delivery: EventDelivery,
}

impl<S: EventSink> Forwarded<S> {
    pub(super) fn emit(&mut self, event: Event) {
        if self.delivery.failure.is_none() {
            let name = event.type_tag();
            if let Err(source) = self.sink.emit(event) {
                self.delivery.failure = Some(EventWriteFailure {
                    event: name,
                    source,
                });
            }
        }
    }

    fn present(&mut self, event: &SessionEvent) {
        if self.delivery.failure.is_none()
            && let Some(mapped) = Event::from_session_event(event)
        {
            self.emit(mapped);
        }
    }

    fn lag(&mut self, dropped: u64) {
        self.delivery.lagged = self.delivery.lagged.saturating_add(dropped);
        self.emit(lag_notice(dropped));
    }
}

/// An approval is live only while Mentra is driving this turn. Once the
/// driver finishes, drain the stream without opening or awaiting questions.
/// Dropping the driver closes the signal and abandons this subscription.
pub(super) async fn forward_events<S: EventSink, A: Approver>(
    mut receiver: SessionEventReceiver,
    sink: S,
    mut done: oneshot::Receiver<()>,
    mut approver: A,
    permissions: SessionPermissionHandle,
) -> Forwarded<S> {
    let mut output = Forwarded {
        sink,
        delivery: EventDelivery::default(),
    };
    let completed = loop {
        let received = tokio::select! {
            biased;
            result = &mut done => break result,
            received = receiver.recv() => received,
        };
        match received {
            Ok(event) => {
                if !matches!(event, SessionEvent::PermissionRequested { .. }) {
                    output.present(&event);
                    continue;
                }
                let notice = tokio::select! {
                    biased;
                    result = &mut done => {
                        if result.is_ok() {
                            output.present(&event);
                        }
                        break result;
                    }
                    notice = resolve_if_permission(&event, &mut approver, &permissions) => notice,
                };
                output.present(&event);
                if let Some(notice) = notice {
                    output.emit(notice);
                }
            }
            Err(RecvError::Lagged(dropped)) => output.lag(dropped),
            Err(RecvError::Closed) => return output,
        }
    };
    if completed.is_ok() {
        loop {
            match receiver.try_recv() {
                Ok(event) => output.present(&event),
                Err(TryRecvError::Lagged(dropped)) => output.lag(dropped),
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
    }
    output
}

/// Answers a pending permission request, and reports when the store failed to
/// record the answer as given.
///
/// The turn is blocked inside mentra waiting for this, so failing to resolve
/// would hang the run — which is what happened before basis answered at all.
async fn resolve_if_permission<A: Approver>(
    event: &SessionEvent,
    approver: &mut A,
    permissions: &SessionPermissionHandle,
) -> Option<Event> {
    let SessionEvent::PermissionRequested {
        request_id,
        tool_call_id,
        tool_name,
        description,
        preview,
        classification,
    } = event
    else {
        return None;
    };

    let answer = approver
        .approve(&ApprovalRequest {
            request_id: request_id.clone(),
            tool_call_id: tool_call_id.clone(),
            tool_name: tool_name.clone(),
            description: description.clone(),
            input: serde_json::from_str(preview)
                .unwrap_or_else(|_| serde_json::Value::String(preview.clone())),
            // Read straight off the event (mentra#21). mentra documents
            // the classification as always present on a live request, but
            // that is mentra's invariant to keep, not basis's to unwrap — a
            // `None` reaches the approver as unknown, which it is told to
            // judge as the worst the call could be.
            side_effect_level: classification.as_ref().map(|c| c.side_effect_level),
        })
        .await;

    // Fallible, though mentra 0.27 closes the cause this used to guard most
    // often. `AllowForSession`/`DenyForSession` remember into
    // `PermissionRuleScope::Process` now (mentra#53) — a rung owned by this
    // live session's own handle, never written to the runtime store — so
    // `remember_rule` for basis's own "…for this session" answers cannot fail
    // to persist; there is nothing to persist. What remains is the older
    // cause: the pending request was already resolved or withdrawn (a
    // timeout, a cancellation) by the time the approver's answer comes back,
    // and there is nothing left to answer.
    //
    // The retry below still tells a recoverable failure from a gone one by
    // what it finds, and is kept for that reason rather than deleted: a
    // request mentra restored (remembering failed but the pending entry lives
    // on) accepts a plain denial, while a request that is simply gone refuses
    // the retry too — silence is right for that half, because mentra already
    // resolved it. Basis's own scope choice cannot hit the first case today,
    // but the function stays correct for any caller of
    // `SessionPermissionHandle::resolve_permission` that remembers into a
    // durable scope through it.
    //
    // What the plain denial *says* depends on what was answered. A refusal
    // that could not be remembered is still exactly the outcome the person
    // chose, so it keeps their own reason — the model must read a human "no",
    // not a store error dressed as one — and the notice says only that the
    // remembering failed. An allow was conditional on being remembered, so it
    // is downgraded fail-closed and both the reason and the notice say the
    // store is why.
    let refused = matches!(
        answer.decision,
        ApprovalDecision::Deny | ApprovalDecision::DenyForSession
    );
    let reason = answer.reason.clone();
    let recorded = permissions.resolve_permission(request_id, permission_decision(answer));
    let Err(error) = recorded else {
        return None;
    };

    let (denied, notice) = if refused {
        let denied = match reason {
            Some(reason) => PermissionDecision::deny().with_reason(reason),
            None => PermissionDecision::deny(),
        };
        (denied, unremembered_notice(tool_name, &error))
    } else {
        let denied = PermissionDecision::deny().with_reason(format!(
            "the approval for {tool_name} could not be recorded ({error}), so the call was denied"
        ));
        (denied, downgraded_notice(tool_name, &error))
    };
    permissions
        .resolve_permission(request_id, denied)
        .is_ok()
        .then_some(notice)
}

/// Restates an approver's answer in the terms mentra resolves with.
///
/// The reason rides along on refusals, because mentra puts it in the tool
/// result the model reads; a refusal that gives none keeps mentra's own
/// wording.
fn permission_decision(answer: ApprovalAnswer) -> PermissionDecision {
    let decision = match answer.decision {
        ApprovalDecision::Allow => PermissionDecision::allow(),
        ApprovalDecision::Deny => PermissionDecision::deny(),
        ApprovalDecision::AllowForSession => {
            PermissionDecision::allow_and_remember(PermissionRuleScope::Process)
        }
        ApprovalDecision::DenyForSession => {
            PermissionDecision::deny_and_remember(PermissionRuleScope::Process)
        }
    };

    match answer.reason {
        Some(reason) => decision.with_reason(reason),
        None => decision,
    }
}

/// A dropped-event notice. The alternative — staying quiet — would leave a
/// client with a stream that silently disagrees with what happened.
fn lag_notice(dropped: u64) -> Event {
    Event::Notice {
        severity: NoticeSeverity::Warning,
        message: format!("event stream lagged; {dropped} event(s) dropped"),
    }
}

/// A refusal stood, but its "…for this session" half was lost: the store
/// could not persist the remembered rule, so this denial applied to this call
/// only and the next call asks again.
fn unremembered_notice(tool_name: &str, error: &RuntimeError) -> Event {
    Event::Notice {
        severity: NoticeSeverity::Warning,
        message: format!(
            "the refusal of {tool_name} could not be remembered ({error}); \
             it applied to this call only"
        ),
    }
}

/// An allow that was conditional on being remembered could not be recorded,
/// so it was downgraded to a denial.
fn downgraded_notice(tool_name: &str, error: &RuntimeError) -> Event {
    Event::Notice {
        severity: NoticeSeverity::Warning,
        message: format!(
            "the answer for {tool_name} could not be recorded ({error}); the call was denied"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lag_notice_says_how_many_were_lost() {
        let Event::Notice { severity, message } = lag_notice(12) else {
            panic!("expected a notice");
        };

        assert_eq!(severity, NoticeSeverity::Warning);
        assert!(message.contains("12"));
    }

    #[test]
    fn the_store_failure_notices_say_which_half_failed() {
        // The two notices answer different questions — "your refusal held but
        // will not be remembered" against "your approval was downgraded" —
        // and a reader must be able to tell them apart from the words alone.
        let error = RuntimeError::Store("disk full".to_string());

        let Event::Notice { severity, message } = unremembered_notice("spawn", &error) else {
            panic!("expected a notice");
        };
        assert_eq!(severity, NoticeSeverity::Warning);
        assert!(message.contains("spawn") && message.contains("could not be remembered"));
        assert!(message.contains("disk full"));

        let Event::Notice { severity, message } = downgraded_notice("spawn", &error) else {
            panic!("expected a notice");
        };
        assert_eq!(severity, NoticeSeverity::Warning);
        assert!(message.contains("spawn") && message.contains("the call was denied"));
        assert!(message.contains("disk full"));
    }
}
